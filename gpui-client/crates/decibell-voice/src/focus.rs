//! The focused stream (`StreamViewPanel.tsx`): the watched stream fills almost the whole voice
//! view (only the bottom control dock remains); overlays fade in with the pointer and out 2.5 s
//! after it rests; window fullscreen puts it over the whole window with its own dock. A click on
//! the video goes back to the grid (Esc too); in fullscreen a double click or Esc leaves
//! fullscreen.
//!
//! The overlays' hide timer exists only while they show; the stats overlay refreshes twice a
//! second only while it is open (its numbers are on screen). The video itself costs one present
//! per picture: nothing here redraws for a frame.
//!
//! In fullscreen the mouse cursor goes with the overlays (`cursor-none` while they are hidden):
//! the same one-shot timer, re-armed by pointer movement only, hides it
//! (`App::hide_cursor_until_mouse_moves`, GPUI patch `0013`), and the platform shows it again
//! when the pointer next moves, which is also what brings the overlays back.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use decibell_common::{NicknameWatch, UserAvatar, Watch, display_name, user_name};
use decibell_model::chat::composer::CoreAttachmentService;
use decibell_model::live::voice::codecs::VideoCodec;
use decibell_model::live::voice::gain::percent_to_gain;
use decibell_model::live::voice::streams::StreamInfo;
use decibell_model::stores::layout::LayoutEvent;
use decibell_model::{Model, Uid, actions};
use decibell_ui::motion::{self, Transition};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, title_tooltip};
use decibell_video::{Codec, DecodeBackend, DecodePath, Fit, StatsSampler, StreamRates, StreamStats, VideoHub, VideoView, Viewer};
use futures::StreamExt as _;
use gpui::{
    App, ClickEvent, Context, Entity, IntoElement, MouseButton, MouseDownEvent, Render, SharedString,
    Subscription, Task, Window, canvas, div, linear_color_stop, linear_gradient, prelude::*, px,
    relative, transparent_black,
};

use crate::rewind::{LIVE_SNAP_MS, MIN_REWIND_SECS, RewindOpen, RewindPhase, RewindSession};
use crate::rewind_bar::{RewindAction, RewindBar, RewindBarState, state_from_status};
use crate::scrim::{self, black, white};
use crate::state::VoiceUi;
use crate::video_events::{StreamStateChanged, StreamStates};
use crate::zoom::StreamZoom;

/// Overlays hide after the pointer has been still this long.
pub const OVERLAY_HIDE: Duration = Duration::from_millis(2500);
/// The stats overlay's refresh while it is open (the renderer published stats every 500 ms).
pub const STATS_REFRESH: Duration = Duration::from_millis(500);
/// Pointer distance above the rail baseline (above any fullscreen dock clearance) that wakes the
/// flush bottom-edge rewind rail while Live.
const REWIND_TRIGGER_ZONE: f32 = 72.;

struct ActiveRewind {
    uid: Uid,
    session: RewindSession,
    viewer: Viewer,
    /// True once the first rewound picture appeared and the live decoder was paused.
    live_paused: bool,
    /// True while re-acquiring the live keyframe for a zero-flash return to Live.
    returning_to_live: bool,
    returning_live_frames_before: u64,
    returning_deadline: Option<Instant>,
    _wake_task: Task<()>,
    _return_task: Option<Task<()>>,
}

#[derive(Clone)]
struct RewindContext {
    server_id: String,
    channel_id: String,
    streamer_uid: Uid,
    has_audio: bool,
    dvr_max_secs: u32,
    available_ms: u64,
}

pub struct FocusView {
    /// The stream on stage, and its live viewer (`None` while live decode is paused during rewind).
    shown: Option<(Uid, Option<Viewer>)>,
    /// Ephemeral Live Stream Rewind session (allocated ONLY while rewound; `None` at Live).
    rewind: Option<ActiveRewind>,
    /// Isolated scrubber bar entity (0 timers while Live & hidden).
    rewind_bar: Entity<RewindBar>,
    /// `watching.fullscreen` at the last look (entering it arms the overlays' timer).
    fullscreen: bool,
    overlay: bool,
    bottom_left_hovered: bool,
    rewind_zone_hovered: bool,
    rewind_bar_shown: bool,
    window_hovered: bool,
    hide_timer: Option<Task<()>>,
    stats: bool,
    stats_timer: Option<Task<()>>,
    sampler: StatsSampler,
    rates: Option<StreamRates>,
    /// The owner's nickname in the voice session's community (the label).
    nickname: NicknameWatch,
    /// The available non-fullscreen stage area (inside padding), as last laid out.
    stage_size: (f32, f32),
    measured: Rc<Cell<(f32, f32)>>,
    /// Optional same-frame main-area outer size pushed by `VoicePane` before child render so the
    /// focused video resizes in zero-lag lockstep with the bottom mini-tiles strip animation.
    synced_stage_size: Option<Rc<Cell<Option<(f32, f32)>>>>,
    /// Window-space origin of the inner non-fullscreen stage box, so tile-focus grow renders
    /// in-tree beneath `VoicePane`'s floating header and bottom control dock.
    stage_origin: Rc<Cell<Option<gpui::Point<gpui::Pixels>>>>,
    /// Growing the video back out of the mini-player (returning to the voice view out of it).
    grow: Option<Grow>,
    /// The video's tab stop outside fullscreen (Enter / Space: back to the grid, as its click; the
    /// context-menu key or Shift+F10: the stream menu, as its right click).
    focus: gpui::FocusHandle,
    /// Where the video was laid out: a stream menu opened from the keyboard sits at its middle.
    bounds: decibell_common::BoundsCell,
    pointer_lock_active: bool,
    cursor_clip_active: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    takeover_was_engaged: bool,
    zoom: StreamZoom,
    plugin_hover: crate::plugin_overlay::HoverState,
    annotations: crate::annotations::AnnotationController,
    _subs: Vec<Subscription>,
    _watch: Watch,
}

/// Animates the video card smoothly from an origin rect (`from`: either the mini-player or a
/// clicked grid stream tile) to its focused stage rect (`to`) in a layer. Frames only while moving.
struct Grow {
    from: gpui::Bounds<gpui::Pixels>,
    /// The video box's own rect, once laid out (the animation starts the frame after).
    to: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    started: Option<std::time::Instant>,
    /// True when zooming out of a grid tile (smooth deceleration); false for mini-player spring.
    from_tile: bool,
}

/// Smooth expand out of the mini-player: decelerates cleanly into the stage rect without
/// overshoot (an overshoot curve pushes the card past `to.left()` over the channels sidebar).
const GROW: Duration = Duration::from_millis(300);
const GROW_EASE: motion::CubicBezier = motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0);
/// Smooth zoom-expand when clicking a stream tile in the voice grid.
const TILE_FOCUS: Duration = Duration::from_millis(260);
const TILE_FOCUS_EASE: motion::CubicBezier = motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0);

impl FocusView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let states = StreamStates::global(cx);
        let model_for_plugins_obs = model.clone();
        let voice_ui = VoiceUi::global(cx);
        let subs = vec![
            cx.observe(&voice.watching, |this, _, cx| this.follow(cx)),
            cx.observe(&voice.streams, |this, _, cx| this.follow(cx)),
            cx.observe(&voice.session, |_, _, cx| cx.notify()),
            cx.observe(&voice.takeover, |_, _, cx| cx.notify()),
            cx.observe(&voice.annotations, |this, _, cx| {
                if this.shown.is_some() {
                    cx.notify();
                }
            }),
            cx.observe(&model.plugins, move |this, _, cx| {
                this.plugin_hover.refresh_from_store(&model_for_plugins_obs, cx);
                cx.notify();
            }),
            cx.observe(&model.live.friends, |_, _, cx| cx.notify()),
            cx.observe(&voice_ui, |this, ui, cx| {
                if let Some(ref rw) = this.rewind {
                    let vol_pct = ui.read(cx).stream_gain.volume;
                    let gain = (percent_to_gain(vol_pct as f64) as f32).clamp(0.0, 1.0);
                    rw.session.set_volume(gain, vol_pct == 0);
                }
            }),
            cx.observe(&model.settings, |this, s, cx| {
                let want = s.read(cx).get().show_stream_stats;
                this.set_stats(want, cx);
            }),
            cx.subscribe(&model.layout, |_, _, e: &LayoutEvent, cx| {
                if *e == LayoutEvent::Panels {
                    cx.notify();
                }
            }),
        ];
        let mut watch = Watch::new();
        watch
            .event(&states, cx, |this: &mut Self, e: &StreamStateChanged| this.focused() == Some(e.0))
            .people(cx, |this: &Self, uid| this.focused() == Some(uid));
        let rewind_bar = cx.new(|_| RewindBar::new());
        let focus_weak_act = cx.entity().downgrade();
        let focus_weak_poll = cx.entity().downgrade();
        rewind_bar.update(cx, |bar, _| {
            bar.bind(
                Rc::new(move |action, cx| {
                    let _ = focus_weak_act.update(cx, |this, cx| this.handle_rewind_action(action, cx));
                }),
                Rc::new(move |cx| {
                    focus_weak_poll
                        .read_with(cx, |this, cx| this.current_rewind_bar_state(cx))
                        .ok()
                        .flatten()
                }),
            );
        });
        let mut this = Self {
            shown: None,
            rewind: None,
            rewind_bar,
            fullscreen: false,
            overlay: false,
            bottom_left_hovered: false,
            rewind_zone_hovered: false,
            rewind_bar_shown: false,
            window_hovered: false,
            hide_timer: None,
            stats: model.settings.read(cx).get().show_stream_stats,
            stats_timer: None,
            sampler: StatsSampler::new(),
            rates: None,
            nickname: NicknameWatch::default(),
            stage_size: (0., 0.),
            measured: Rc::new(Cell::new((0., 0.))),
            synced_stage_size: None,
            stage_origin: Rc::new(Cell::new(None)),
            grow: None,
            focus: cx.focus_handle().tab_index(0).tab_stop(true),
            bounds: decibell_common::BoundsCell::new(),
            pointer_lock_active: false,
            cursor_clip_active: Rc::new(Cell::new(None)),
            takeover_was_engaged: false,
            zoom: StreamZoom::new(),
            plugin_hover: crate::plugin_overlay::HoverState::default(),
            annotations: crate::annotations::AnnotationController::default(),
            _subs: subs,
            _watch: watch,
        };
        // Dropped while our own preview has the gain at 0 (the watch list emptied: Stop watching,
        // Stop sharing, leaving): put the slider's value back, as the renderer's unmount cleanup
        // does, or every stream watched later is silent while its slider shows 100 %.
        cx.set_global(ActiveFocusView(cx.entity().downgrade()));
        cx.on_release(|this, cx| {
            this.rewind = None;
            this.rewind_bar.update(cx, |b, _| b.stop_timer());
            crate::players::Players::set_rewind_suspended(None, cx);
            decibell_core::api::voice::set_stream_audio_suppressed(None);
            if let Some(ui) = VoiceUi::try_global(cx) {
                ui.update(cx, |u, cx| u.release_preview_mute(cx));
            }
        })
        .detach();
        this.follow(cx);
        // Mount check for mini-player grow (tile-focus grow is armed inside `follow`).
        if this.grow.is_none() && this.shown.is_some() && !cx.reduce_motion() {
            let from = crate::state::VoiceUi::try_global(cx).and_then(|ui| ui.update(cx, |u, _| u.take_grow_from()));
            this.grow = from
                .filter(|r| r.size.width >= px(1.))
                .map(|from| Grow { from, to: Rc::default(), started: None, from_tile: false });
        }
        this
    }

    /// Pre-seeds the inner stage origin & size from `VoicePane`'s body bounds so tile-focus
    /// animations can start on frame 0 with no 1-frame flash before the first layout pass.
    pub fn seed_stage_bounds(&mut self, body_bounds: gpui::Bounds<gpui::Pixels>, fullscreen: bool) {
        let (pad_x, pad_y) = if fullscreen { (0., 0.) } else { (16., 8.) };
        let w = (f32::from(body_bounds.size.width) - 2. * pad_x).floor().max(0.);
        let h = (f32::from(body_bounds.size.height) - 2. * pad_y).floor().max(0.);
        if w > 0. && h > 0. {
            self.stage_origin.set(Some(body_bounds.origin + gpui::point(px(pad_x), px(pad_y))));
            self.measured.set((w, h));
            self.stage_size = (w, h);
        }
    }

    /// Share `VoicePane`'s live main-area size so `FocusView` resizes on the exact same frame as
    /// the bottom mini-tiles strip animation (zero 1-frame lag).
    pub fn with_synced_stage_size(mut self, cell: Rc<Cell<Option<(f32, f32)>>>) -> Self {
        self.synced_stage_size = Some(cell);
        self
    }

    fn focused(&self) -> Option<Uid> {
        self.shown.as_ref().map(|(uid, _)| *uid)
    }

    /// Hold a viewer of the focused stream (the new one before the old one goes).
    fn follow(&mut self, cx: &mut Context<Self>) {
        let model = Model::global(cx).clone();
        let voice = &model.live.voice;
        let me = model.auth.read(cx).uid;
        let (connected, in_call) = {
            let s = voice.session.read(cx);
            (s.connected(), s.call_peer.is_some())
        };
        let live: HashSet<Uid> =
            voice.streams.read(cx).session(connected.as_ref(), in_call).iter().map(|s| s.owner_uid).collect();
        let focused = voice.watching.read(cx).focused.filter(|u| live.contains(u));
        self.nickname.follow(connected.as_ref().map(|k| k.0), focused.unwrap_or(0), cx);
        // Entering fullscreen: the overlays show for their 2.5 s and then go with the cursor,
        // also when the pointer never moves again (the button that was under it moved away).
        let fullscreen = voice.watching.read(cx).fullscreen && focused.is_some();
        if std::mem::replace(&mut self.fullscreen, fullscreen) != fullscreen && fullscreen {
            self.poke(cx);
        }
        if focused != self.focused() {
            self.exit_rewind_immediate(cx);
            let prev = self.focused();
            let prev_live = prev.is_some_and(|u| live.contains(&u));
            if prev_live && crate::annotations::can_annotate_focused(prev, cx) {
                self.annotations.cancel_active(prev, cx);
            } else {
                self.annotations.discard_active(prev, cx);
            }
            self.shown = focused.map(|uid| (uid, Some(crate::players::viewer(uid, cx))));
            self.sampler = StatsSampler::new();
            self.rates = None;
            self.zoom.reset_immediate();
            if let Some(uid) = focused {
                if !cx.reduce_motion() {
                    let from_tile = crate::state::VoiceUi::try_global(cx)
                        .and_then(|ui| ui.update(cx, |u, _| u.take_tile_focus_rect(uid)));
                    if let Some(from) = from_tile.filter(|r| r.size.width >= px(1.)) {
                        self.grow = Some(Grow { from, to: Rc::default(), started: None, from_tile: true });
                    }
                }
            } else {
                self.grow = None;
            }
            if self.shown.is_none() {
                self.stats_timer = None;
                self.hide_timer = None;
                self.bottom_left_hovered = false;
                self.rewind_zone_hovered = false;
                self.rewind_bar_shown = false;
                self.rewind_bar.update(cx, |bar, _| bar.stop_timer());
            } else {
                // Briefly reveal the bottom-left username + strip toggle and top capsules when
                // focusing a stream so the controls are immediately discoverable. The bottom-edge
                // rewind rail stays hidden until the pointer dips near the bottom edge or rewinds.
                self.poke(cx);
                if self.stats && self.stats_timer.is_none() {
                    self.start_stats_timer(cx);
                }
                self.rewind_zone_hovered = false;
                self.rewind_bar_shown = false;
                self.rewind_bar.update(cx, |bar, _| bar.stop_timer());
            }
            // Our own preview: the (global) stream-audio gain is muted while it shows, restored
            // when it goes (switching to someone else's, or leaving).
            let own = focused == Some(me) && me > 0;
            VoiceUi::global(cx).update(cx, |u, cx| u.set_preview_mute(own, cx));
            cx.notify();
        }
    }

    /// Pointer moved over the video: show the overlays, hide them after it rests.
    fn poke(&mut self, cx: &mut Context<Self>) {
        if !self.overlay {
            self.overlay = true;
            cx.notify();
        }
        self.hide_timer = Some(cx.spawn(async |this, cx| {
            cx.background_executor().timer(OVERLAY_HIDE).await;
            let _ = this.update(cx, |this, cx| {
                this.hide(cx);
                // The pointer rested on the video: in fullscreen the cursor goes too.
                rest_cursor(cx);
            });
        }));
    }

    fn hide(&mut self, cx: &mut Context<Self>) {
        if self.bottom_left_hovered
            || self.rewind_bar.read(cx).is_hovered()
            || self
                .rewind
                .as_ref()
                .is_some_and(|rw| rw.session.status().phase == RewindPhase::Paused)
        {
            self.hide_timer = None;
            return;
        }
        self.hide_timer = None;
        let mut changed = false;
        if self.rewind_zone_hovered {
            self.rewind_zone_hovered = false;
            changed = true;
        }
        if self.overlay {
            self.overlay = false;
            changed = true;
        }
        if self.rewind.is_none() && self.rewind_bar_shown {
            self.rewind_bar_shown = false;
            self.rewind_bar.update(cx, |bar, _| bar.stop_timer());
        }
        if changed {
            cx.notify();
        }
    }

    fn rewind_context(&self, cx: &App) -> Option<RewindContext> {
        let uid = self.focused()?;
        let model = Model::global(cx);
        let me = model.auth.read(cx).uid;
        if uid == me {
            return None;
        }
        let session = model.live.voice.session.read(cx);
        if session.call_peer.is_some() {
            return None;
        }
        let key = session.connected()?;
        let info = model
            .live
            .voice
            .streams
            .read(cx)
            .session(Some(&key), false)
            .into_iter()
            .find(|s| s.owner_uid == uid)?;
        if !info.clippable {
            return None;
        }
        let clip_cfg = model.community(key.0, cx)?.clips.read(cx).config.clone();
        if clip_cfg.dvr_mode == 0 {
            return None;
        }
        let dvr_max_secs = clip_cfg.max_duration_secs.clamp(15, 60) as u32;
        let max_ms = (dvr_max_secs as u64) * 1000;
        let epoch_since = decibell_core::media::frame_crypto::earliest_clip_epoch().map(|(_, ts)| ts);
        let seen_since = model.live.voice.streams.read(cx).seen_since(uid);
        let start = match (epoch_since, seen_since) {
            (Some(a), Some(b)) => a.max(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        let available_ms = (start.elapsed().as_millis() as u64).min(max_ms);
        Some(RewindContext {
            server_id: key.0.wire(),
            channel_id: key.1.to_string(),
            streamer_uid: uid,
            has_audio: info.has_audio,
            dvr_max_secs,
            available_ms,
        })
    }

    fn current_rewind_bar_state(&self, cx: &App) -> Option<RewindBarState> {
        if let Some(ref rw) = self.rewind {
            let st = rw.session.status();
            return Some(state_from_status(&st, rw.returning_to_live));
        }
        let ctx = self.rewind_context(cx)?;
        Some(RewindBarState {
            window_ms: ctx.available_ms,
            max_ms: (ctx.dvr_max_secs as u64) * 1000,
            behind_live_ms: 0,
            rewound: false,
            paused: false,
            returning_to_live: false,
            loading: false,
            edge_nudged: false,
            cached_fracs: Vec::new(),
        })
    }

    fn start_rewind(&mut self, initial_offset_ms: u64, start_paused: bool, cx: &mut Context<Self>) {
        let Some(ctx) = self.rewind_context(cx) else {
            return;
        };
        let Some(attachments) = CoreAttachmentService::attachments() else {
            return;
        };
        let dev_name = {
            let s = Model::global(cx).settings.read(cx).get();
            if s.separate_stream_output {
                s.stream_output_device.clone()
            } else {
                s.output_device.clone()
            }
        };
        let vol_pct = VoiceUi::global(cx).read(cx).stream_gain.volume;
        let volume = (percent_to_gain(vol_pct as f64) as f32).clamp(0.0, 1.0);
        let muted = vol_pct == 0;

        decibell_core::api::voice::set_stream_audio_suppressed(Some(ctx.streamer_uid));

        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = tx.unbounded_send(());
        });
        let session = RewindSession::open(RewindOpen {
            server_id: ctx.server_id,
            channel_id: ctx.channel_id,
            streamer_uid: ctx.streamer_uid,
            has_audio: ctx.has_audio,
            dvr_max_secs: ctx.dvr_max_secs,
            initial_offset_ms,
            start_paused,
            volume,
            muted,
            video_hub: VideoHub::global(cx),
            attachments,
            output: decibell_media::device_output(dev_name),
            on_change,
        });
        let viewer = session.viewer();
        let wake_task = cx.spawn(async move |this, cx| {
            while rx.next().await.is_some() {
                if this.update(cx, |this, cx| this.on_rewind_changed(cx)).is_err() {
                    break;
                }
            }
        });

        let st = session.status();
        self.rewind = Some(ActiveRewind {
            uid: ctx.streamer_uid,
            session,
            viewer,
            live_paused: false,
            returning_to_live: false,
            returning_live_frames_before: 0,
            returning_deadline: None,
            _wake_task: wake_task,
            _return_task: None,
        });
        self.rewind_bar
            .update(cx, |bar, cx| bar.set_state(state_from_status(&st, false), true, cx));
        self.poke(cx);
        cx.notify();
    }

    fn on_rewind_changed(&mut self, cx: &mut Context<Self>) {
        let Some(ref mut rw) = self.rewind else {
            return;
        };
        let status = rw.session.status();
        if matches!(status.phase, RewindPhase::Ended(_)) {
            self.return_to_live(cx);
            return;
        }
        // Single-decoder handoff: once the rewind decoder paints its first picture,
        // pause the live decoder until the viewer returns to Live.
        let uid = rw.uid;
        let should_pause_live = !rw.live_paused && !rw.returning_to_live && status.has_picture;
        if should_pause_live {
            rw.live_paused = true;
            if let Some((shown_uid, ref mut live_v)) = self.shown {
                if shown_uid == uid {
                    *live_v = None;
                }
            }
            crate::players::Players::set_rewind_suspended(Some(uid), cx);
        }
        let returning = rw.returning_to_live;
        self.rewind_bar
            .update(cx, |bar, cx| bar.set_state(state_from_status(&status, returning), true, cx));
        cx.notify();
    }

    fn return_to_live(&mut self, cx: &mut Context<Self>) {
        let Some(ref mut rw) = self.rewind else {
            return;
        };
        if rw.returning_to_live {
            return;
        }
        let uid = rw.uid;
        rw.returning_to_live = true;
        // Re-acquire live viewer (triggers immediate unthrottled KEYFRAME_REQUEST) while
        // keeping the last rewound picture visible for a zero-black-flash handoff.
        let live_viewer = if let Some((shown_uid, ref mut slot)) = self.shown {
            if shown_uid == uid {
                let v = slot.get_or_insert_with(|| crate::players::viewer(uid, cx)).clone();
                Some(v)
            } else {
                None
            }
        } else {
            None
        };
        crate::players::Players::set_rewind_suspended(None, cx);

        let Some(live_v) = live_viewer else {
            self.exit_rewind_immediate(cx);
            return;
        };
        let before = live_v.stream().stats().decoded;
        let deadline = Instant::now() + Duration::from_millis(1500);
        rw.returning_live_frames_before = before;
        rw.returning_deadline = Some(deadline);
        let status = rw.session.status();
        self.rewind_bar
            .update(cx, |bar, cx| bar.set_state(state_from_status(&status, true), true, cx));

        let live_check = live_v.clone();
        rw._return_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(25)).await;
                let done = live_check.stream().stats().decoded > before || Instant::now() >= deadline;
                if done {
                    let _ = this.update(cx, |this, cx| this.finish_return_to_live(cx));
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn finish_return_to_live(&mut self, cx: &mut Context<Self>) {
        if self.rewind.take().is_some() {
            decibell_core::api::voice::set_stream_audio_suppressed(None);
            crate::players::Players::set_rewind_suspended(None, cx);
            if let Some(st) = self.current_rewind_bar_state(cx) {
                let want_timer = self.rewind_bar_shown && st.window_ms < st.max_ms;
                self.rewind_bar.update(cx, |bar, cx| bar.set_state(st, want_timer, cx));
            } else {
                self.rewind_bar_shown = false;
                self.rewind_bar.update(cx, |bar, _| bar.stop_timer());
            }
            cx.notify();
        }
    }

    fn exit_rewind_immediate(&mut self, cx: &mut Context<Self>) {
        if self.rewind.take().is_some() {
            decibell_core::api::voice::set_stream_audio_suppressed(None);
            crate::players::Players::set_rewind_suspended(None, cx);
            self.rewind_bar_shown = false;
            self.rewind_bar.update(cx, |bar, _| bar.stop_timer());
            if let Some((uid, ref mut slot)) = self.shown {
                if slot.is_none() {
                    *slot = Some(crate::players::viewer(uid, cx));
                }
            }
        }
    }

    fn handle_rewind_action(&mut self, action: RewindAction, cx: &mut Context<Self>) {
        match action {
            RewindAction::ReturnToLive => {
                self.return_to_live(cx);
                if !self.window_hovered {
                    self.hide(cx);
                } else {
                    self.poke(cx);
                }
            }
            RewindAction::TogglePause => {
                if let Some(ref rw) = self.rewind {
                    if rw.returning_to_live {
                        return;
                    }
                    let paused = rw.session.status().phase == RewindPhase::Paused;
                    rw.session.set_paused(!paused);
                    self.poke(cx);
                } else {
                    self.start_rewind(0, true, cx);
                }
            }
            RewindAction::ScrubPreview { offset_from_live_ms } => {
                if let Some(ref rw) = self.rewind {
                    if !rw.returning_to_live {
                        rw.session.seek_preview(offset_from_live_ms);
                    }
                } else {
                    self.start_rewind(offset_from_live_ms, false, cx);
                    if let Some(ref rw) = self.rewind {
                        rw.session.seek_preview(offset_from_live_ms);
                    }
                }
            }
            RewindAction::ScrubCommit { offset_from_live_ms } => {
                if offset_from_live_ms <= LIVE_SNAP_MS {
                    self.return_to_live(cx);
                } else if let Some(ref rw) = self.rewind {
                    if rw.returning_to_live {
                        self.exit_rewind_immediate(cx);
                        self.start_rewind(offset_from_live_ms, false, cx);
                    } else {
                        rw.session.seek_exact(offset_from_live_ms, true);
                    }
                } else {
                    self.start_rewind(offset_from_live_ms, false, cx);
                }
                if !self.window_hovered {
                    self.hide(cx);
                } else {
                    self.poke(cx);
                }
            }
        }
    }

    fn handle_rewind_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let Some(uid) = self.focused() else {
            return false;
        };
        let model = Model::global(cx);
        if model.live.voice.takeover.read(cx).has_kb_mouse(uid)
            || model.live.voice.annotations.read(cx).active
        {
            return false;
        }
        let available = self
            .rewind_context(cx)
            .is_some_and(|c| c.available_ms as f32 >= MIN_REWIND_SECS * 1000.0)
            || self.rewind.is_some();
        if !available {
            return false;
        }
        match key {
            "left" => {
                self.seek_relative_ms(-5_000, cx);
                true
            }
            "right" => {
                if self.rewind.is_some() {
                    self.seek_relative_ms(5_000, cx);
                    true
                } else {
                    false
                }
            }
            "space" => {
                self.handle_rewind_action(RewindAction::TogglePause, cx);
                true
            }
            "end" => {
                if self.rewind.is_some() {
                    self.return_to_live(cx);
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn seek_relative_ms(&mut self, delta_ms: i64, cx: &mut Context<Self>) {
        let Some(ctx) = self.rewind_context(cx) else {
            return;
        };
        let active_rw = self.rewind.as_ref().filter(|rw| !rw.returning_to_live);
        let rewound = active_rw.is_some();
        let (cur_behind, max_behind) = match active_rw {
            Some(rw) => {
                let st = rw.session.status();
                let max_ms = if st.earliest_us > 0 && st.server_now_us > st.earliest_us {
                    st.window_ms()
                } else {
                    ctx.available_ms
                };
                (st.behind_live_ms(), max_ms)
            }
            None => (0, ctx.available_ms),
        };
        match step_behind_live_ms(cur_behind, delta_ms, max_behind, rewound) {
            StepOutcome::NoOp => {}
            StepOutcome::ReturnToLive => {
                self.return_to_live(cx);
            }
            StepOutcome::Seek { offset_from_live_ms } => {
                if let Some(ref rw) = self.rewind {
                    if rw.returning_to_live {
                        self.exit_rewind_immediate(cx);
                        self.start_rewind(offset_from_live_ms, false, cx);
                    } else {
                        let resume = rw.session.status().phase != RewindPhase::Paused;
                        rw.session.seek_exact(offset_from_live_ms, resume);
                        let st = rw.session.status();
                        self.rewind_bar
                            .update(cx, |bar, cx| bar.set_state(state_from_status(&st, false), true, cx));
                    }
                } else {
                    self.start_rewind(offset_from_live_ms, false, cx);
                }
            }
        }
        self.poke(cx);
    }

    fn start_stats_timer(&mut self, cx: &mut Context<Self>) {
        self.sample(cx);
        self.stats_timer = Some(cx.spawn(async |this, cx| {
            loop {
                cx.background_executor().timer(STATS_REFRESH).await;
                if this.update(cx, |this, cx| this.sample(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    fn set_stats(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.stats == enabled {
            return;
        }
        self.stats = enabled;
        self.stats_timer = None;
        if self.stats && self.shown.is_some() {
            self.start_stats_timer(cx);
        }
        cx.notify();
    }

    fn sample(&mut self, cx: &mut Context<Self>) {
        let active_viewer = self
            .rewind
            .as_ref()
            .filter(|rw| rw.live_paused || rw.session.status().has_picture)
            .map(|rw| rw.viewer.clone())
            .or_else(|| self.shown.as_ref().and_then(|(_, v)| v.clone()));
        if let Some(viewer) = active_viewer {
            let stats = viewer.stream().stats();
            self.rates = Some(self.sampler.sample(&stats));
            cx.notify();
        }
    }

    fn set_stage_size(&mut self, size: (f32, f32), cx: &mut Context<Self>) {
        if self.stage_size != size {
            self.stage_size = size;
            cx.notify();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepOutcome {
    NoOp,
    ReturnToLive,
    Seek { offset_from_live_ms: u64 },
}

/// Computes the target offset for a relative rewind/skip shortcut (`delta_ms < 0` rewinds
/// further into the past; `delta_ms > 0` skips forward toward Live).
/// Skipping forward when less than `delta_ms` behind Live (or landing within `LIVE_SNAP_MS`)
/// returns to Live.
fn step_behind_live_ms(cur_behind_ms: u64, delta_ms: i64, max_behind_ms: u64, rewound: bool) -> StepOutcome {
    if delta_ms > 0 {
        if !rewound {
            return StepOutcome::NoOp;
        }
        let skip = delta_ms as u64;
        if cur_behind_ms < skip || cur_behind_ms - skip <= LIVE_SNAP_MS {
            StepOutcome::ReturnToLive
        } else {
            StepOutcome::Seek { offset_from_live_ms: cur_behind_ms - skip }
        }
    } else if delta_ms < 0 {
        let next = cur_behind_ms
            .saturating_add(delta_ms.unsigned_abs())
            .min(max_behind_ms);
        if next <= LIVE_SNAP_MS || (rewound && next == cur_behind_ms) {
            StepOutcome::NoOp
        } else {
            StepOutcome::Seek { offset_from_live_ms: next }
        }
    } else {
        StepOutcome::NoOp
    }
}

/// Whether the flush bottom-edge rewind rail should be shown.
///
/// While Live, casual mouse motion across the upper/middle stream leaves the rail hidden;
/// it only wakes when the pointer enters the bottom proximity band (or directly hovers/drags
/// the rail). Once actively rewound, moving the pointer or pressing a rewind key reveals it
/// briefly alongside the hover overlay, and pausing keeps it pinned until resumed.
fn should_show_rewind_rail(
    available: bool,
    bar_hovered: bool,
    paused: bool,
    bottom_zone_hovered: bool,
    rewound: bool,
    overlay_awake: bool,
) -> bool {
    available
        && (bar_hovered
            || paused
            || (bottom_zone_hovered && overlay_awake)
            || (rewound && overlay_awake))
}

/// Whether pointer coordinate `y` lies within `trigger_h` pixels of the bottom of `bounds`.
fn in_bottom_rewind_zone(bounds: gpui::Bounds<gpui::Pixels>, y: gpui::Pixels, trigger_h: f32) -> bool {
    let h = f32::from(bounds.size.height);
    if h <= 1.0 {
        return false;
    }
    let from_bottom = f32::from(bounds.bottom() - y);
    from_bottom >= 0.0 && from_bottom <= trigger_h
}

/// The footage's dimensions in pixels: the live decoded picture first (exact even after a
/// mid-stream resize), falling back to the stream's announced resolution while the first frame is
/// loading, and finally `16:9` if neither is known yet.
fn stream_dimensions(picture: Option<(u32, u32)>, stats: (u32, u32), info: &StreamInfo) -> (u32, u32) {
    if let Some((w, h)) = picture.filter(|&(w, h)| w > 0 && h > 0) {
        return (w, h);
    }
    if stats.0 > 0 && stats.1 > 0 {
        return stats;
    }
    if info.width > 0 && info.height > 0 {
        return (info.width, info.height);
    }
    (16, 9)
}

/// The non-fullscreen focused card's outer size (px): aspect-matched to the stream's footage
/// `picture` inside the available stage box `avail`, accounting for the card's `border` (1 px on
/// each side) so the inner video area matches the footage aspect ratio with no letterbox or
/// pillarbox bars.
///
/// Returns `None` before the stage has been measured.
pub(crate) fn fit_card(avail: (f32, f32), picture: (u32, u32), border: f32) -> Option<(f32, f32)> {
    let (avail_w, avail_h) = avail;
    if avail_w <= 0. || avail_h <= 0. {
        return None;
    }
    let (pw, ph) = match picture {
        (w, h) if w > 0 && h > 0 => (w as f32, h as f32),
        _ => (16., 9.),
    };
    let max_inner_w = (avail_w - 2. * border).max(1.);
    let max_inner_h = (avail_h - 2. * border).max(1.);
    let scale = (max_inner_w / pw).min(max_inner_h / ph);
    let inner_w = (pw * scale).round().clamp(1., max_inner_w);
    let inner_h = (ph * scale).round().clamp(1., max_inner_h);
    Some(((inner_w + 2. * border).min(avail_w), (inner_h + 2. * border).min(avail_h)))
}

/// The pointer has rested over a stream for [`OVERLAY_HIDE`] and the overlays went: while the
/// stream fills the window (`watching.fullscreen`) the mouse cursor is hidden until it moves
/// (`StreamViewPanel.tsx`: `cursor-none` while fullscreen and the overlays are hidden).
pub fn rest_cursor(cx: &mut App) {
    let popover_open = decibell_ui::any_popover_open()
        || VoiceUi::try_global(cx).is_some_and(|ui| ui.read(cx).popover.is_some());
    if popover_open {
        return;
    }
    let fullscreen = cx.try_global::<Model>().is_some_and(|m| m.live.voice.watching.read(cx).fullscreen);
    if fullscreen {
        cx.hide_cursor_until_mouse_moves();
        CURSOR_RESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Times [`rest_cursor`] hid the cursor (self-tests).
pub static CURSOR_RESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Times the focused view grew out of the mini-player (self-tests).
pub static GROWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// With test probes on: the focused stream's video (the voice view's or a call's) as a tab stop,
    /// by owner ([`focused_stage_stream`]).
    static STAGE_FOCUS: std::cell::RefCell<Option<(Uid, gpui::FocusHandle)>> = const { std::cell::RefCell::new(None) };
}

/// Records the stage's focused stream video and its tab stop (with test probes on).
pub(crate) fn record_stage_focus(uid: Uid, focus: &gpui::FocusHandle) {
    if decibell_shell::probes::enabled() {
        STAGE_FOCUS.with(|s| *s.borrow_mut() = Some((uid, focus.clone())));
    }
}

/// Whose focused stream video holds the keyboard focus (with test probes on; none otherwise).
pub fn focused_stage_stream(window: &Window) -> Option<Uid> {
    STAGE_FOCUS.with(|s| s.borrow().as_ref().filter(|(_, focus)| focus.is_focused(window)).map(|(uid, _)| *uid))
}

/// The global stream-audio gain as the focused view drives it: the linear `0%–300%`
/// perceptual loudness slider, and whether the preview of our own stream holds it at 0.
/// Each change returns the linear amplitude gain to hand the core when it moves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StreamGain {
    /// The slider, `0..=300` perceptual loudness percent (default `100` = 0 dB).
    pub volume: u16,
    preview_muted: bool,
}

impl StreamGain {
    pub fn new() -> Self {
        Self::with_volume(100)
    }

    pub fn with_volume(volume: u16) -> Self {
        Self { volume: volume.min(300), preview_muted: false }
    }

    /// The focused stream changed: 0 while it is our own, the slider's value when it stops being.
    pub fn preview(&mut self, own: bool) -> Option<f64> {
        if own == self.preview_muted {
            return None;
        }
        self.preview_muted = own;
        Some(if own { 0. } else { self.level() })
    }

    /// The slider moved.
    pub fn set(&mut self, volume: u16) -> Option<f64> {
        let volume = volume.min(300);
        if self.volume == volume {
            return None;
        }
        self.volume = volume;
        Some(self.level())
    }

    /// The view goes (the renderer's unmount cleanup, which exists only while the preview is
    /// ours): exactly the slider's value back, or nothing when the preview didn't touch the gain.
    pub fn release(&mut self) -> Option<f64> {
        self.preview(false)
    }

    fn level(&self) -> f64 {
        decibell_model::live::voice::gain::percent_to_gain(self.volume as f64)
    }
}

/// The last stream-audio gain handed to the core, for the self-tests (the core has no getter).
pub use decibell_model::actions::voice::stream_gain_sent;

/// The global stream-audio gain: to the running engine, and kept by the model for every engine
/// after it (a rejoin, a channel switch, a DM call: audit 2, L-4).
pub fn set_stream_volume(volume: f64, cx: &mut App) {
    decibell_model::actions::voice::set_stream_gain(volume, cx);
}

struct ActiveFocusView(gpui::WeakEntity<FocusView>);
impl gpui::Global for ActiveFocusView {}

/// Window-level keyboard shortcuts for a focused rewindable stream (`←` / `→` ±5 s,
/// `Space` play/pause, `End` jump to Live). Called from the root element's bubble-phase
/// `on_key_down` so shortcuts work even when `FocusView` itself doesn't hold keyboard focus
/// (e.g. right after clicking a grid tile), without interfering with text inputs, modals,
/// popovers, remote takeover, or live annotations.
pub fn handle_window_key(event: &gpui::KeyDownEvent, window: &Window, cx: &mut App) -> bool {
    let m = event.keystroke.modifiers;
    if m.control || m.alt || m.shift || m.platform {
        return false;
    }
    let key = event.keystroke.key.as_str();
    if !matches!(key, "left" | "right" | "space" | "end") {
        return false;
    }
    if decibell_text::input::text_field_focused(window)
        || decibell_ui::topmost_modal(cx).is_some()
        || decibell_ui::any_popover_open()
    {
        return false;
    }
    let Some(model) = cx.try_global::<Model>().cloned() else {
        return false;
    };
    if model.nav.read(cx).active_view != decibell_model::stores::navigation::ActiveView::Voice {
        return false;
    }
    {
        let overlays = model.overlays.read(cx);
        if overlays.active_modal.is_some()
            || overlays.profile_popup.is_some()
            || overlays.context_menu.is_some()
        {
            return false;
        }
    }
    let Some(weak) = cx.try_global::<ActiveFocusView>().map(|g| g.0.clone()) else {
        return false;
    };
    weak.update(cx, |this, cx| this.handle_rewind_key(key, cx))
        .unwrap_or(false)
}

/// Escape while the voice view is open steps back: fullscreen → windowed, then focused → grid.
/// The root calls it for an Escape nothing focused took (a dialog, a menu, a text field come
/// first); true when it was used.
pub fn escape(cx: &mut App) -> bool {
    let Some(model) = cx.try_global::<Model>().cloned() else { return false };
    if model.nav.read(cx).active_view != decibell_model::stores::navigation::ActiveView::Voice {
        return false;
    }
    if let Some(ui) = VoiceUi::try_global(cx)
        && ui.read(cx).popover.is_some()
    {
        ui.update(cx, |u, cx| u.close_popover(cx));
        return true;
    }
    if model.live.voice.annotations.read(cx).active {
        model.live.voice.annotations.update(cx, |a, cx| a.set_active(false, cx));
        return true;
    }
    let (focused, fullscreen) = {
        let w = model.live.voice.watching.read(cx);
        (w.focused, w.fullscreen)
    };
    let focused_person = VoiceUi::try_global(cx).and_then(|ui| ui.read(cx).focused_person);
    if fullscreen {
        set_fullscreen(false, cx);
        true
    } else if focused.is_some() || focused_person.is_some() {
        unfocus_to_grid(cx);
        true
    } else {
        false
    }
}

/// Unfocus the active stream or participant tile back to the voice grid while keeping the current
/// fullscreen state (so clicking a focused tile while in fullscreen voice view returns to the
/// fullscreen voice grid).
pub(crate) fn unfocus_to_grid(cx: &mut App) {
    let model = Model::global(cx).clone();
    model.live.voice.annotations.update(cx, |a, cx| a.set_active(false, cx));
    model.live.voice.watching.update(cx, |w, cx| w.set_focused(None, cx));
    if let Some(ui) = VoiceUi::try_global(cx) {
        ui.update(cx, |u, cx| u.set_focused_person(None, cx));
    }
}

pub(crate) fn set_fullscreen(on: bool, cx: &mut App) {
    let model = Model::global(cx).clone();
    model.live.voice.watching.update(cx, |w, cx| w.set_fullscreen(on, cx));
}

/// The square button over video (`OverlayButton`): 28 × 28 obsidian HUD button matching the
/// focused stream capsules, or the accent while active.
pub fn overlay_button(
    id: &'static str,
    title: &'static str,
    icon: IconName,
    active: bool,
    cx: &App,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let theme = cx.theme();
    let (bg, hover, fg, border) = if active {
        (theme.color_accent, theme.color_accent_hover, theme.color_on_accent, theme.color_accent)
    } else {
        (
            scrim::hud_bg(),
            gpui::hsla(225. / 360., 0.24, 0.14, 0.92),
            theme.color_text_bright,
            scrim::hud_border(),
        )
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .size(px(28.))
        .items_center()
        .justify_center()
        .rounded(px(7.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .shadow(theme.shadow_float.clone())
        .hover(move |s| s.bg(hover))
        .cursor_pointer()
        .tooltip(title_tooltip(title))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .relative()
        .children(decibell_shell::probes::probe(id))
        .child(Icon::new(icon).size(px(15.)).color(fg))
}

/// Format the active chroma subsampling for the stream stats overlay.
fn format_chroma(stats: &StreamStats) -> &'static str {
    if stats.chroma_444 {
        "4:4:4"
    } else if stats.width > 0 {
        "4:2:0"
    } else {
        "—"
    }
}

/// Format the local decode path and API (e.g. `"Hardware (D3D11VA)"`,
/// `"Hardware (Vulkan Video)"`, `"Software (FFmpeg)"`, `"Software (dav1d)"`).
fn format_decode_path(stats: &StreamStats) -> String {
    if let Some(backend) = stats.backend {
        let codec = stats.codec.unwrap_or(Codec::H264);
        match backend {
            DecodeBackend::Software => backend.display_name(codec).to_string(),
            _ => format!("Hardware ({})", backend.display_name(codec)),
        }
    } else if let Some(path) = stats.path {
        match path {
            DecodePath::Hardware => "Hardware".into(),
            DecodePath::Software => "Software".into(),
        }
    } else {
        "—".into()
    }
}

/// Format the streamer's encode path and API (e.g. `"Hardware (NVENC)"`,
/// `"Software (SVT-AV1)"`). Prefers the live in-band keyframe tag so remote
/// viewers see the exact path & API without server changes, falling back to
/// our own `LiveStream::encoder` label before the first keyframe arrives.
fn format_encode_path(stats: &StreamStats, own_encoder: Option<&str>, current_codec: VideoCodec) -> String {
    if let Some(enc) = stats.encode_backend {
        return enc.display_path().to_string();
    }
    if let Some(label) = own_encoder.map(str::trim).filter(|s| !s.is_empty()) {
        if label.starts_with("NVENC") {
            return "Hardware (NVENC)".into();
        }
        if label.starts_with("AMF") {
            return "Hardware (AMF)".into();
        }
        if label.starts_with("Quick Sync") {
            return "Hardware (Quick Sync)".into();
        }
        if label.starts_with("VAAPI") || label.starts_with("VA-API") {
            return "Hardware (VA-API)".into();
        }
        return label.to_string();
    }
    if current_codec == VideoCodec::H264Sw {
        return "Software".into();
    }
    "—".into()
}

/// Format live measured stream bitrate (`StreamRates::kbit_per_s`) for the
/// stream stats overlay.
fn format_live_bitrate(kbit_per_s: f64) -> String {
    if !kbit_per_s.is_finite() || kbit_per_s <= 0.5 {
        return "—".into();
    }
    if kbit_per_s < 1000.0 {
        format!("{} kbps", kbit_per_s.round() as u32)
    } else {
        format!("{:.1} Mbps", kbit_per_s / 1000.0)
    }
}

/// Format our own outgoing stream's encoder picture bitrate target vs ceiling
/// and AIMD congestion state. Returns `(label, warn)` when an outgoing native
/// stream is active.
fn format_bitrate_target(state: decibell_core::media::stream_counters::OutgoingBitrateState) -> Option<(String, bool)> {
    use decibell_model::live::voice::go_live::format_bitrate;
    if state.configured_picture_kbps == 0 || state.effective_picture_kbps == 0 {
        return None;
    }
    if !state.auto_bitrate {
        return Some((format!("{} (Manual)", format_bitrate(state.effective_picture_kbps)), false));
    }
    if state.is_backed_off() {
        let tag = if state.congested { "Congested" } else { "Recovering" };
        return Some((
            format!(
                "{} / {} ({})",
                format_bitrate(state.effective_picture_kbps),
                format_bitrate(state.configured_picture_kbps),
                tag,
            ),
            true,
        ));
    }
    Some((format!("{} (Auto)", format_bitrate(state.configured_picture_kbps)), false))
}

/// `StreamStatsOverlay`: diagnostic stats card over video in the shared obsidian HUD surface.
/// Shows codec, chroma subsampling (4:4:4 vs 4:2:0), resolution, live bitrate (plus encoder
/// target/congestion state for our own stream), frame rates, queue/drops, and both the
/// streamer's encode path/API and our local decode path/API.
pub fn stats_overlay(info: &StreamInfo, stats: &decibell_video::StreamStats, rates: Option<StreamRates>, encoder: Option<SharedString>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let codec = stats
        .codec
        .map(|c| c.label())
        .unwrap_or_else(|| scrim::short_codec(info.current_codec).unwrap_or("—"))
        .to_string();
    let chroma = format_chroma(&stats).to_string();
    let resolution = if stats.width > 0 { format!("{}×{}", stats.width, stats.height) } else { "—".into() };
    let rates = rates.unwrap_or_default();
    let bitrate = format_live_bitrate(rates.kbit_per_s);
    let own_target = encoder
        .is_some()
        .then(decibell_core::media::stream_counters::outgoing_bitrate)
        .and_then(format_bitrate_target);
    let encode_path = format_encode_path(&stats, encoder.as_deref(), info.current_codec);
    let decode_path = format_decode_path(&stats);
    let mut rows: Vec<(&str, String, bool)> = vec![
        ("Codec", codec, false),
        ("Chroma", chroma, false),
        ("Resolution", resolution, false),
        ("Bitrate", bitrate, false),
    ];
    if let Some((target, warn)) = own_target {
        rows.push(("Target", target, warn));
    }
    rows.extend([
        ("Input", format!("{} fps", rates.input_fps.round()), false),
        ("Decode", format!("{} fps", rates.decoded_fps.round()), false),
        ("Queue", stats.queue.to_string(), stats.queue > 3),
        ("Dropped", decibell_model::regional::Regional::get().group(stats.dropped), stats.dropped > 0),
        ("Encode path", encode_path, false),
        ("Decode path", decode_path, false),
    ]);
    div()
        .min_w(px(210.))
        .rounded(px(7.))
        .border_1()
        .border_color(scrim::hud_border())
        .bg(scrim::hud_bg())
        .px_3()
        .py_2()
        .shadow(theme.shadow_float.clone())
        .children(rows.into_iter().map(|(k, v, warn)| {
            div()
                .flex()
                .justify_between()
                .gap_4()
                .child(Label::new(k).font(FontRole::Meta).size(11.).line_height(17.5).color(theme.color_text_muted))
                .child(
                    Label::new(SharedString::from(v))
                        .font(FontRole::Meta)
                        .size(11.)
                        .weight(500.)
                        .line_height(17.5)
                        .color(if warn { theme.color_warning } else { theme.color_text_primary }),
                )
        }))
}

impl Render for FocusView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("FocusView");
        let model = Model::global(cx).clone();
        let me = model.auth.read(cx).uid;
        let fullscreen = model.live.voice.watching.read(cx).fullscreen;
        let (connected, in_call) = {
            let s = model.live.voice.session.read(cx);
            (s.connected(), s.call_peer.is_some())
        };
        let Some((uid, live_viewer_opt)) = self.shown.clone() else {
            crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
            crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, false, window);
            self.takeover_was_engaged = false;
            self.zoom.reset_immediate();
            self.plugin_hover.clear();
            return div().size_full().into_any_element();
        };
        let rewind_display = self
            .rewind
            .as_ref()
            .filter(|rw| rw.uid == uid && (rw.live_paused || rw.session.status().has_picture))
            .map(|rw| rw.viewer.clone());
        let rewound_now = self.rewind.as_ref().is_some_and(|rw| rw.uid == uid && !rw.returning_to_live);
        let Some(viewer) = rewind_display.or(live_viewer_opt) else {
            return div().size_full().into_any_element();
        };
        let Some(info) = model.live.voice.streams.read(cx).session(connected.as_ref(), in_call).into_iter().find(|s| s.owner_uid == uid)
        else {
            crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
            crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, false, window);
            self.takeover_was_engaged = false;
            self.zoom.reset_immediate();
            self.plugin_hover.clear();
            return div().size_full().into_any_element();
        };
        let own = uid == me;
        record_stage_focus(uid, &self.focus);
        let server = connected.as_ref().map(|k| k.0);
        let owner_name = user_name(uid, &info.owner_name, cx);
        let shown_name = display_name(server, uid, &owner_name, cx);
        let label: SharedString = if own { "Your screen".into() } else { format!("{shown_name}'s screen").into() };
        decibell_shell::probes::text("focus-label", &label);
        let state = StreamStates::global(cx).read(cx).get(uid);
        let preview_paused = own && (state.paused || !decibell_harness::focus::window_focused(window, cx));
        let rewind_has_pic = self
            .rewind
            .as_ref()
            .is_some_and(|rw| rw.uid == uid && rw.session.status().has_picture);
        let (has_picture, stalled) = if self.rewind.as_ref().is_some_and(|rw| rw.uid == uid) {
            (rewind_has_pic || state.picture.is_some(), false)
        } else {
            (state.picture.is_some(), state.stalled && viewer.stream().is_stalled())
        };
        let rewind_ctx = self.rewind_context(cx);
        if self.rewind.is_some() && rewind_ctx.is_none() {
            let ent = cx.entity().downgrade();
            window.defer(cx, move |_, cx| {
                let _ = ent.update(cx, |this, cx| this.return_to_live(cx));
            });
        }
        let stats = viewer.stream().stats();
        let picture_size = stream_dimensions(state.picture, (stats.width, stats.height), &info);
        let effective_stage_size = self
            .synced_stage_size
            .as_ref()
            .and_then(|c| c.get())
            .map(|(w, h)| {
                let (pad_x, pad_y) = if fullscreen { (0., 0.) } else { (16., 8.) };
                ((w - 2. * pad_x).floor().max(0.), (h - 2. * pad_y).floor().max(0.))
            })
            .filter(|&(w, h)| w > 0. && h > 0.)
            .unwrap_or(self.stage_size);
        let fitted = (!fullscreen).then(|| fit_card(effective_stage_size, picture_size, 1.)).flatten();
        let video_fit = if !fullscreen && fitted.is_some() && has_picture { Fit::Cover } else { Fit::Contain };
        let encoder = own.then(|| model.live.voice.own_stream.read(cx).live().map(|l| l.encoder.clone())).flatten();
        let win_hovered = window.is_window_hovered();
        if !win_hovered {
            if self.window_hovered {
                self.hide_timer = None;
                self.overlay = false;
                self.plugin_hover.clear();
            }
            self.bottom_left_hovered = false;
            self.rewind_zone_hovered = false;
        }
        self.window_hovered = win_hovered;
        // The overlays fade in 150 ms (`transition-opacity duration-150`): frames only while
        // they move.
        let t = motion::transition_flag(window, cx, "focus-overlay", self.overlay, Transition::new(150, motion::EASE));
        decibell_shell::probes::flag("focus-overlay", self.overlay);
        let radius = cx.theme().radius_lg;
        // Where the video sits, for the mini-player's shrink (and the grow out of it).
        let ui = VoiceUi::try_global(cx);
        let grow_to = self.grow.as_ref().map(|g| g.to.clone());
        let rect_ready = fullscreen || fitted.is_some();
        let record = canvas(
            move |bounds, window, cx| {
                if !rect_ready {
                    return;
                }
                if let Some(ui) = &ui {
                    ui.update(cx, |u, _| u.record_full_rect(bounds));
                }
                if let Some(to) = &grow_to
                    && to.get().is_none()
                {
                    to.set(Some(bounds));
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        // The grow out of the mini-player or a grid stream tile: where the video is this frame
        // (None: in its place). Tile-focus renders in-tree (`grow_inline`) so `VoicePane`'s
        // floating header and bottom control dock remain painted in front throughout the zoom;
        // mini-player grow uses a deferred layer so it can travel across pane boundaries.
        let mut grow_layer = None;
        let mut grow_inline = None;
        let mut growing = false;
        if let Some(grow) = &mut self.grow {
            growing = true;
            let from_tile = grow.from_tile;
            let inline_origin = from_tile.then(|| self.stage_origin.get()).flatten();
            let build_card = |size: gpui::Size<gpui::Pixels>, fit: Fit, card_radius: gpui::Pixels, cx: &App| {
                let inner_radius = (card_radius - px(1.)).max(px(0.));
                div()
                    .w(size.width)
                    .h(size.height)
                    .overflow_hidden()
                    .rounded(card_radius)
                    .when(!fullscreen, |this| {
                        this.border_1()
                            .border_color(cx.theme().color_border)
                            .shadow(cx.theme().shadow_float.clone())
                    })
                    .bg(black(1.))
                    .child(VideoView::new(&viewer).fit(fit).rounded(inner_radius))
            };
            match grow.to.get() {
                None => {
                    // Waiting one frame for `record` to capture the target rect: hold the card at
                    // `from` in-tree so there's no blank flash before the zoom begins.
                    if let Some(origin) = inline_origin {
                        let fit = if has_picture { Fit::Cover } else { Fit::Contain };
                        grow_inline = Some(
                            div()
                                .absolute()
                                .left(grow.from.left() - origin.x)
                                .top(grow.from.top() - origin.y)
                                .child(build_card(grow.from.size, fit, radius, cx)),
                        );
                    } else {
                        grow_layer = Some(decibell_ui::layer(
                            5,
                            decibell_ui::Placed::new(decibell_ui::Placement::At(grow.from.origin))
                                .child(build_card(grow.from.size, Fit::Contain, radius, cx)),
                        ));
                    }
                }
                Some(to) => {
                    let started = *grow.started.get_or_insert_with(|| {
                        if !from_tile {
                            GROWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        std::time::Instant::now()
                    });
                    let dur = if from_tile { TILE_FOCUS } else { GROW };
                    let ease = if from_tile { TILE_FOCUS_EASE } else { GROW_EASE };
                    let t = (started.elapsed().as_secs_f32() / dur.as_secs_f32()).min(1.);
                    if t >= 1. {
                        growing = false;
                    } else {
                        let e = ease.y(t as f64) as f32;
                        let lerp = |a: gpui::Pixels, b: gpui::Pixels| a + (b - a) * e;
                        let (from, at) = (grow.from, gpui::point(lerp(grow.from.left(), to.left()), lerp(grow.from.top(), to.top())));
                        let size = gpui::size(lerp(from.size.width, to.size.width), lerp(from.size.height, to.size.height));
                        let fit = if from_tile && !fullscreen && has_picture { Fit::Cover } else { Fit::Contain };
                        let card_radius = if fullscreen { lerp(radius, px(0.)) } else { radius };
                        let card = build_card(size, fit, card_radius, cx);
                        if let Some(origin) = inline_origin {
                            grow_inline = Some(
                                div()
                                    .absolute()
                                    .left(at.x - origin.x)
                                    .top(at.y - origin.y)
                                    .child(card),
                            );
                        } else {
                            grow_layer = Some(decibell_ui::layer(
                                5,
                                decibell_ui::Placed::new(decibell_ui::Placement::At(at)).child(card),
                            ));
                        }
                        window.request_animation_frame();
                    }
                }
            }
        }
        if !growing && self.grow.take().is_some() {
            window.request_animation_frame();
        }

        let own_uid = model.auth.read(cx).uid;
        let _ = own_uid;
        let (takeover_kbm, takeover_engaged, takeover_relative, takeover_confine) = {
            let t = model.live.voice.takeover.read(cx);
            (
                t.has_kb_mouse(uid),
                t.is_engaged(uid),
                t.is_relative_mouse(uid),
                t.is_confine_cursor(uid),
            )
        };
        let kbm_engaged_now = takeover_kbm && takeover_engaged;
        if !window.is_window_active() && self.annotations.space_held() {
            self.annotations.set_space_held(false);
        }
        if kbm_engaged_now {
            // Remote control uses exact unzoomed stream coordinates and disables annotations.
            self.zoom.reset_immediate();
            let (had_laser, stroke_id) = self.annotations.take_discard_state();
            let deactivate = model.live.voice.annotations.read(cx).active;
            if had_laser || stroke_id.is_some() || deactivate {
                window.defer(cx, move |_, cx| {
                    crate::annotations::AnnotationController::apply_discard_locally(
                        uid,
                        had_laser,
                        stroke_id,
                        cx,
                    );
                    if deactivate {
                        let annotations = Model::global(cx).live.voice.annotations.clone();
                        annotations.update(cx, |a, cx| a.set_active(false, cx));
                    }
                });
            }
        }
        let can_annotate = crate::annotations::can_annotate_focused(Some(uid), cx);
        let annotate_active = can_annotate && !kbm_engaged_now && model.live.voice.annotations.read(cx).active;
        if (kbm_engaged_now || annotate_active) && rewound_now {
            let ent = cx.entity().downgrade();
            window.defer(cx, move |_, cx| {
                let _ = ent.update(cx, |this, cx| this.return_to_live(cx));
            });
        }
        if !annotate_active
            && (self.annotations.is_dragging()
                || self.annotations.is_editing_text()
                || self.annotations.space_held())
        {
            let (had_laser, stroke_id) = self.annotations.take_discard_state();
            if had_laser || stroke_id.is_some() {
                window.defer(cx, move |_, cx| {
                    crate::annotations::AnnotationController::apply_discard_locally(
                        uid,
                        had_laser,
                        stroke_id,
                        cx,
                    );
                });
            }
        }
        if kbm_engaged_now && !window.is_window_active() {
            window.defer(cx, |_, cx| decibell_model::actions::takeover::viewer_set_engaged(false, cx));
        } else if kbm_engaged_now && !self.takeover_was_engaged {
            window.focus(&self.focus, cx);
        }
        self.takeover_was_engaged = kbm_engaged_now && window.is_window_active();
        let want_pointer_lock =
            takeover_kbm && takeover_engaged && takeover_relative && window.is_window_active();
        let want_cursor_clip = takeover_kbm
            && takeover_engaged
            && !takeover_relative
            && takeover_confine
            && !growing
            && window.is_window_active();
        if !want_cursor_clip {
            crate::takeover::sync_cursor_clip(&self.cursor_clip_active, None, window);
        }
        crate::takeover::sync_pointer_lock(&mut self.pointer_lock_active, want_pointer_lock, window);
        let bounds_now = self.bounds.get();
        let viewport = if let Some((w, h)) = fitted {
            ((w - 2.).max(0.), (h - 2.).max(0.))
        } else if f32::from(bounds_now.size.width) > 1. && f32::from(bounds_now.size.height) > 1. {
            (f32::from(bounds_now.size.width), f32::from(bounds_now.size.height))
        } else {
            effective_stage_size
        };
        let zoom_frame = self.zoom.sample(viewport, picture_size, window);
        let zoomed = self.zoom.is_zoomed();
        let dragging_zoom = self.zoom.is_dragging();
        let (stream_w, stream_h) = picture_size;
        let bounds_for_move = self.bounds.clone();
        let bounds_for_down = self.bounds.clone();
        let bounds_for_rdown = self.bounds.clone();
        let bounds_for_mdown = self.bounds.clone();
        let bounds_for_x1 = self.bounds.clone();
        let bounds_for_x2 = self.bounds.clone();
        let bounds_for_key = self.bounds.clone();
        let bounds_for_scroll = self.bounds.clone();
        let bounds_for_plugin = self.bounds.clone();
        let bounds_for_ann_down = self.bounds.clone();
        let bounds_for_ann_move = self.bounds.clone();
        let model_for_plugin = model.clone();
        let focus_handle = self.focus.clone();
        let takeover_chip = crate::takeover::viewer_status_chip(uid, &label, cx);

        let rewind_bar_hovered = self.rewind_bar.read(cx).is_hovered();
        let rewind_paused = self
            .rewind
            .as_ref()
            .is_some_and(|rw| rw.uid == uid && rw.session.status().phase == RewindPhase::Paused);
        let show_rewind_bar = !growing
            && !kbm_engaged_now
            && !annotate_active
            && !preview_paused
            && (self.rewind.as_ref().is_some_and(|rw| rw.uid == uid)
                || rewind_ctx
                    .as_ref()
                    .is_some_and(|c| c.available_ms as f32 >= MIN_REWIND_SECS * 1000.0));
        let overlay_t = if growing {
            0.
        } else if self.bottom_left_hovered || rewind_bar_hovered || rewind_paused {
            1.
        } else {
            t
        };
        let want_rewind_visible = should_show_rewind_rail(
            show_rewind_bar,
            rewind_bar_hovered,
            rewind_paused,
            self.rewind_zone_hovered,
            self.rewind.is_some(),
            self.overlay,
        );
        let rewind_t = if growing {
            0.
        } else {
            motion::transition_flag(
                window,
                cx,
                "focus-rewind-rail",
                want_rewind_visible,
                Transition::new(160, motion::EASE),
            )
        };
        if want_rewind_visible != self.rewind_bar_shown {
            self.rewind_bar_shown = want_rewind_visible;
            if self.rewind.is_none() {
                let bar = self.rewind_bar.clone();
                if want_rewind_visible {
                    if let Some(st) = self.current_rewind_bar_state(cx) {
                        let want_timer = st.window_ms < st.max_ms;
                        window.defer(cx, move |_, cx| {
                            bar.update(cx, |b, cx| b.set_state(st, want_timer, cx));
                        });
                    }
                } else {
                    window.defer(cx, move |_, cx| {
                        bar.update(cx, |b, _| b.stop_timer());
                    });
                }
            }
        }
        let my_freq = model.live.voice.session.read(cx).frequency;
        let has_other_tiles = !in_call
            && (model
                .live
                .voice
                .participants
                .read(cx)
                .list()
                .iter()
                .any(|p| p.uid == me || p.state.frequency == my_freq)
                || model.live.voice.streams.read(cx).session(connected.as_ref(), false).len() > 1);
        let showing_tiles = model.layout.read(cx).prefs().voice_focus_tiles;
        // In windowed mode `VoicePane` already reserves the top header (56 px) and bottom dock
        // (82 px) outside `FocusView`; in fullscreen the overlays float over the video (except
        // when the bottom strip is shown, which already sits above the bottom dock).
        let (top_inset, bottom_inset): (f32, f32) = if fullscreen {
            (60., if has_other_tiles && showing_tiles { 12. } else { 80. })
        } else {
            (12., 12.)
        };
        let dock_clearance = (bottom_inset - 12.).max(0.);
        let rewind_trigger_h = dock_clearance + REWIND_TRIGGER_ZONE;
        let drag_entity = cx.entity().downgrade();
        let ann_drag_guard = self.annotations.drag_guard(
            annotate_active && !growing && !preview_paused && has_picture,
            {
                let entity = drag_entity.clone();
                move |pos, _, cx| {
                    let _ = entity.update(cx, |this, cx| {
                        if !this.annotations.is_dragging() {
                            return;
                        }
                        let mut inner = bounds_for_ann_move.get();
                        if !fullscreen {
                            inner.origin += gpui::point(px(1.), px(1.));
                            inner.size.width = (inner.size.width - px(2.)).max(px(0.));
                            inner.size.height = (inner.size.height - px(2.)).max(px(0.));
                        }
                        if this.annotations.on_mouse_move(uid, pos, inner, picture_size, &this.zoom, cx) {
                            cx.notify();
                        }
                    });
                }
            },
            {
                let entity = drag_entity.clone();
                move |_, cx| {
                    let _ = entity.update(cx, |this, cx| {
                        if this.annotations.on_mouse_up(uid, cx) {
                            cx.notify();
                        }
                    });
                }
            },
        );
        let drag_guard = self.zoom.drag_guard(
            {
                let entity = drag_entity.clone();
                move |pos, _, cx| {
                    let _ = entity.update(cx, |this, cx| {
                        if this.zoom.on_drag_move(pos) {
                            cx.notify();
                        }
                    });
                }
            },
            {
                let entity = drag_entity.clone();
                move |_, cx| {
                    let _ = entity.update(cx, |this, cx| {
                        if this.zoom.end_drag() {
                            cx.notify();
                        }
                    });
                }
            },
        );
        let minimap = (!growing && !kbm_engaged_now && !preview_paused)
            .then(|| {
                let entity_down = drag_entity.clone();
                let entity_reset = drag_entity;
                self.zoom.minimap(
                    "focus-zoom",
                    &viewer,
                    zoom_frame,
                    viewport,
                    picture_size,
                    bottom_inset + 38. * rewind_t,
                    12.,
                    window,
                    cx,
                    move |pos, sz, _, cx| {
                        let _ = entity_down.update(cx, |this, cx| {
                            if this.zoom.begin_minimap(pos, sz) {
                                cx.notify();
                            }
                        });
                    },
                    move |_, cx| {
                        let _ = entity_reset.update(cx, |this, cx| {
                            if this.zoom.reset_animated(cx.reduce_motion()) {
                                cx.notify();
                            }
                        });
                    },
                )
            })
            .flatten();
        let video_content = self.zoom.video_element(
            &viewer,
            zoom_frame,
            video_fit,
            (!fullscreen).then_some(radius - px(1.)),
            viewport,
            picture_size,
        );
        let annotation_layer = (!growing && !preview_paused && has_picture)
            .then(|| {
                crate::annotations::render_annotation_layer(
                    uid,
                    viewport,
                    picture_size,
                    &self.zoom,
                    self.annotations.text_draft(),
                    window,
                    cx,
                )
            })
            .flatten();
        let annotation_toolbar = (!growing && !kbm_engaged_now)
            .then(|| crate::annotations::render_annotation_toolbar("focus", uid, own, bottom_inset, window, cx))
            .flatten();
        let plugin_pills = (!growing)
            .then(|| crate::plugin_overlay::render_scrim_pills(&model, cx))
            .unwrap_or_default();
        let has_plugin_pills = !plugin_pills.is_empty();
        let chroma_444 = viewer.stream().stats().chroma_444;
        let quality_capsule = scrim::quality_pill(&info, true, chroma_444, cx);
        let stats_top = if has_plugin_pills { top_inset + 36. } else { top_inset };
        let theme = cx.theme();

        let video_box = div()
            .id("focus-video")
            .relative()
            .flex()
            .map(|this| match fitted {
                Some((w, h)) => this.flex_none().w(px(w)).h(px(h)),
                None => this.size_full(),
            })
            .items_center()
            .justify_center()
            .overflow_hidden()
            .when(!growing, |this| this.bg(black(1.)))
            .child(self.bounds.probe())
            .map(|this| {
                if !fullscreen {
                    crate::tiles::tab_stop(this.track_focus(&self.focus), &[], cx)
                        .rounded(radius)
                        .when(!growing, |this| {
                            this.border_1()
                                .border_color(if takeover_engaged { theme.color_accent } else { theme.color_border })
                        })
                } else {
                    this.track_focus(&self.focus)
                }
            })
            .when(!takeover_kbm && annotate_active && !self.annotations.space_held(), |this| {
                this.cursor_crosshair()
            })
            .when(!takeover_kbm && (!annotate_active || self.annotations.space_held()) && zoomed, |this| {
                if dragging_zoom { this.cursor_grabbing() } else { this.cursor_grab() }
            })
            .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                if !crate::takeover::handle_viewer_mouse_down(uid, bounds_for_rdown.get(), stream_w, stream_h, e, cx) {
                    crate::state::open_stream_menu(uid, e.position, cx);
                }
            })
            // The keyboard's way to the same menu (audit 2, D-7).
            .on_key_down(cx.listener(move |this, e: &gpui::KeyDownEvent, window, cx| {
                if crate::takeover::handle_viewer_key_down(uid, e, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if annotate_active && this.annotations.on_key_down(uid, e, cx) {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if decibell_ui::opens_context_menu(&e.keystroke) {
                    cx.stop_propagation();
                    crate::state::open_stream_menu(uid, bounds_for_key.get().center(), cx);
                    return;
                }
                let m = e.keystroke.modifiers;
                if !m.control && !m.alt && !m.shift && !m.platform
                    && this.handle_rewind_key(e.keystroke.key.as_str(), cx)
                {
                    cx.stop_propagation();
                }
            }))
            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                cx.stop_propagation();
                if this.annotations.take_click_suppressed() || annotate_active {
                    return;
                }
                if this.zoom.take_drag_click_suppressed() {
                    return;
                }
                if this.zoom.is_zoomed() {
                    if e.click_count() == 2 && this.zoom.reset_animated(cx.reduce_motion()) {
                        cx.notify();
                    }
                    return;
                }
                if !takeover_kbm {
                    unfocus_to_grid(cx)
                }
            }))
            .on_key_up(cx.listener(move |this, e: &gpui::KeyUpEvent, _, cx| {
                if e.keystroke.key == "space" && this.annotations.space_held() {
                    this.annotations.set_space_held(false);
                    cx.notify();
                }
                if crate::takeover::handle_viewer_key_up(uid, e, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_modifiers_changed(move |e: &gpui::ModifiersChangedEvent, _, cx| {
                if crate::takeover::handle_viewer_modifiers_changed(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_down.get(), stream_w, stream_h, e, cx) {
                    window.focus(&focus_handle, cx);
                    cx.stop_propagation();
                    return;
                }
                if !growing && annotate_active && !preview_paused && has_picture {
                    let mut inner = bounds_for_ann_down.get();
                    if !fullscreen {
                        inner.origin += gpui::point(px(1.), px(1.));
                        inner.size.width = (inner.size.width - px(2.)).max(px(0.));
                        inner.size.height = (inner.size.height - px(2.)).max(px(0.));
                    }
                    if this.annotations.on_mouse_down(uid, e.position, inner, picture_size, &this.zoom, cx) {
                        window.focus(&focus_handle, cx);
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                }
                if !growing && this.zoom.begin_pan(e.position) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Middle, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_mdown.get(), stream_w, stream_h, e, cx) {
                    cx.stop_propagation();
                    return;
                }
                if !growing && this.zoom.begin_pan(e.position) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Navigate(gpui::NavigationDirection::Back), move |e: &MouseDownEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_x1.get(), stream_w, stream_h, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_down(MouseButton::Navigate(gpui::NavigationDirection::Forward), move |e: &MouseDownEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_down(uid, bounds_for_x2.get(), stream_w, stream_h, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_up(MouseButton::Left, cx.listener(move |this, e: &gpui::MouseUpEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_up(uid, e, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.annotations.on_mouse_up(uid, cx) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_up(MouseButton::Right, move |e: &gpui::MouseUpEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_up(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_mouse_up(MouseButton::Middle, move |e: &gpui::MouseUpEvent, _, cx| {
                if crate::takeover::handle_viewer_mouse_up(uid, e, cx) {
                    cx.stop_propagation();
                }
            })
            .on_scroll(cx.listener(move |this, e: &gpui::ScrollEvent, _, cx| {
                if crate::takeover::handle_viewer_wheel(uid, e, cx) {
                    cx.stop_propagation();
                    return;
                }
                if growing || kbm_engaged_now || !has_picture || preview_paused {
                    return;
                }
                let mut inner = bounds_for_scroll.get();
                if !fullscreen {
                    inner.origin += gpui::point(px(1.), px(1.));
                    inner.size.width = (inner.size.width - px(2.)).max(px(0.));
                    inner.size.height = (inner.size.height - px(2.)).max(px(0.));
                }
                if this.zoom.on_wheel(e, inner, picture_size, cx.reduce_motion()) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(move |this, e: &gpui::MouseMoveEvent, _, cx| {
                let move_bounds = bounds_for_move.get();
                crate::takeover::handle_viewer_mouse_move(uid, move_bounds, stream_w, stream_h, e, cx);
                if this.annotations.is_dragging() {
                    // Handled window-wide at Capture phase by `ann_drag_guard`.
                    return;
                }
                if !kbm_engaged_now {
                    this.poke(cx);
                }
                let in_rewind_zone = show_rewind_bar
                    && !kbm_engaged_now
                    && in_bottom_rewind_zone(move_bounds, e.position.y, rewind_trigger_h);
                if this.rewind_zone_hovered != in_rewind_zone {
                    this.rewind_zone_hovered = in_rewind_zone;
                    cx.notify();
                }
                let suppressed = growing || kbm_engaged_now || annotate_active || this.zoom.is_dragging() || preview_paused || !has_picture;
                let mut inner = bounds_for_plugin.get();
                if !fullscreen {
                    inner.origin += gpui::point(px(1.), px(1.));
                    inner.size.width = (inner.size.width - px(2.)).max(px(0.));
                    inner.size.height = (inner.size.height - px(2.)).max(px(0.));
                }
                if this.plugin_hover.update_pointer(
                    e.position,
                    inner,
                    picture_size,
                    &this.zoom,
                    suppressed,
                    &model_for_plugin,
                    cx,
                ) {
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if !*hovered {
                    if this.rewind_zone_hovered {
                        this.rewind_zone_hovered = false;
                        cx.notify();
                    }
                    if this.plugin_hover.clear() {
                        cx.notify();
                    }
                    this.hide(cx)
                }
            }))
            .children(decibell_shell::probes::probe("focus-video"))
            .children(crate::takeover::window_mouse_up_guard(uid, kbm_engaged_now))
            .children(ann_drag_guard)
            .children(drag_guard)
            .child(crate::takeover::cursor_clip_guard(
                self.cursor_clip_active.clone(),
                want_cursor_clip,
                stream_w,
                stream_h,
            ))
            .child(record)
            .child(div().size_full().when(!growing, |this| this.child(video_content)))
            .children(annotation_layer)
            .children(grow_layer)
            .when(preview_paused && !growing, |this| {
                this.child(scrim::preview_paused(false, cx).when(!fullscreen, |d| d.rounded(radius - px(1.))))
            })
            .when(!preview_paused && !has_picture, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(decibell_ui::Spinner::new().size(px(32.)).color(theme.color_accent)),
                )
            })
            .when(!preview_paused && has_picture && stalled, |this| {
                this.child(scrim::reconnecting(cx).when(!fullscreen, |d| d.rounded(radius - px(1.))))
            })
            .children(takeover_chip)
            .children(minimap)
            .children(annotation_toolbar)
            .children((!growing && !kbm_engaged_now && !dragging_zoom && !preview_paused && has_picture)
                .then(|| crate::plugin_overlay::render_tooltip_card(&self.plugin_hover, viewport, cx))
                .flatten())
            .children((!growing && !kbm_engaged_now && !preview_paused)
                .then(|| crate::plugin_overlay::render_inspector_drawer(&model, top_inset, bottom_inset, cx))
                .flatten())
            .when(self.stats && !growing, |this| {
                this.child(
                    div()
                        .absolute()
                        .left_3()
                        .top(px(stats_top))
                        .child(stats_overlay(&info, &stats, self.rates, encoder.clone(), cx)),
                )
            })
            // Top left: empty unless a plugin overlay capsule is active (stream owner & avatar live
            // in the floating voice header; quality & codec sit at the top right).
            .when(has_plugin_pills, |this| {
                this.child(
                    div()
                        .absolute()
                        .left_3()
                        .top(px(top_inset))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .opacity(overlay_t)
                        .when(overlay_t == 0., |this| this.invisible())
                        .children(plugin_pills),
                )
            })
            // Top right: fullscreen exit hint (when fullscreen) + segmented quality & codec capsule.
            .when(fullscreen || quality_capsule.is_some(), |this| {
                this.child(
                    div()
                        .id("focus-controls")
                        .absolute()
                        .right_3()
                        .top(px(top_inset))
                        .flex()
                        .items_center()
                        .gap_2()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .opacity(overlay_t)
                        .when(overlay_t == 0., |this| this.invisible())
                        .when(fullscreen, |this| {
                            this.child(Label::new("Esc to exit").size(11.).color(white(0.5)).nowrap())
                        })
                        .children(quality_capsule),
                )
            })
            // Soft bottom feather behind the flush hairline rewind rail (two-tier ease-out fade
            // so there is never a hard seam; pointer-transparent and clipped to card radius).
            .when(show_rewind_bar && rewind_t > 0.001, |this| {
                let corner = if fullscreen { px(0.) } else { (radius - px(1.)).max(px(0.)) };
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(px(56. + dock_clearance))
                        .opacity(rewind_t)
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom_0()
                                .h(relative(0.5))
                                .rounded_bl(corner)
                                .rounded_br(corner)
                                .bg(linear_gradient(
                                    0.,
                                    linear_color_stop(black(0.68), 0.),
                                    linear_color_stop(black(0.24), 1.),
                                )),
                        )
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .top_0()
                                .h(relative(0.5))
                                .bg(linear_gradient(
                                    0.,
                                    linear_color_stop(black(0.24), 0.),
                                    linear_color_stop(transparent_black(), 1.),
                                )),
                        ),
                )
            })
            // Bottom left: stream owner's username pill + toggle button for the smaller bottom
            // tiles strip (shown in community voice; glides up 12 px when the bottom hairline rail
            // appears underneath so it stays level with the right-aligned rewind controls).
            .when(!in_call && !growing, |this| {
                let owner_name = user_name(uid, &info.owner_name, cx);
                let shown_owner = display_name(connected.as_ref().map(|k| k.0), uid, &owner_name, cx);
                this.child(
                    div()
                        .id("focus-bottom-left")
                        .absolute()
                        .left_3()
                        .bottom(px(bottom_inset + 12. * rewind_t))
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .opacity(overlay_t)
                        .when(overlay_t == 0., |d| d.invisible())
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                            let hovered = *hovered && window.is_window_hovered();
                            if this.bottom_left_hovered != hovered {
                                this.bottom_left_hovered = hovered;
                                cx.notify();
                            }
                        }))
                        .child(
                            div()
                                .flex()
                                .h(px(28.))
                                .max_w(px(260.))
                                .items_center()
                                .gap_1p5()
                                .rounded(theme.radius_md)
                                .border_1()
                                .border_color(scrim::hud_border())
                                .bg(scrim::hud_bg())
                                .pl(px(6.))
                                .pr_2p5()
                                .child(UserAvatar::new(uid, owner_name, 16.))
                                .child(
                                    div().min_w_0().child(
                                        Label::new(shown_owner)
                                            .font(FontRole::Channel)
                                            .size(theme.scaled.text_meta)
                                            .weight(600.)
                                            .color(theme.color_text_bright)
                                            .truncate(),
                                    ),
                                ),
                        )
                        .when(has_other_tiles, |this| {
                            this.child(crate::tiles::focus_strip_toggle_button(showing_tiles, true, cx))
                        }),
                )
            })
            // Bottom edge: flush hairline Live Stream Rewind scrubber + compact right-aligned
            // micro-controls (wakes only near the bottom edge while Live, or while rewound/paused).
            .when(show_rewind_bar && rewind_t > 0.001, |this| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(px(dock_clearance - 6. * (1. - rewind_t)))
                        .opacity(rewind_t)
                        .child(self.rewind_bar.clone()),
                )
            });

        let measured = self.measured.clone();
        let stage_origin = self.stage_origin.clone();
        let this = cx.entity().downgrade();
        let stage_probe = canvas(
            move |bounds, window, cx| {
                stage_origin.set(Some(bounds.origin));
                let w = f32::from(bounds.size.width).floor().max(0.);
                let h = f32::from(bounds.size.height).floor().max(0.);
                if measured.get() != (w, h) {
                    measured.set((w, h));
                    let this = this.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = this.update(cx, |this, cx| this.set_stage_size((w, h), cx));
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let stage = div()
            .relative()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .when(fullscreen, |this| this.bg(black(1.)))
            .child(stage_probe)
            .child(video_box)
            .children(grow_inline);
        let root = if fullscreen {
            stage
        } else {
            div().size_full().px_4().py_2().child(stage)
        };
        root.id("focus-backdrop")
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if this.annotations.take_click_suppressed() || annotate_active {
                    return;
                }
                if this.zoom.take_drag_click_suppressed() || this.zoom.is_zoomed() {
                    return;
                }
                if !takeover_kbm {
                    unfocus_to_grid(cx);
                }
            }))
            .into_any_element()
    }
}

/// "Stop watching" over the focused video (`handleStopWatching`): in a DM call leaves fullscreen
/// too; in community voice unfocuses back to the voice grid (staying fullscreen if the voice view
/// is fullscreen).
pub fn stop_watching(uid: Uid, cx: &mut App) {
    let model = Model::global(cx).clone();
    let me = model.auth.read(cx).uid;
    let in_call = model.live.voice.session.read(cx).call_peer.is_some();
    let fullscreen = model.live.voice.watching.read(cx).fullscreen;
    if in_call {
        if uid != me {
            actions::calls::unwatch_call_stream(uid, cx);
        } else {
            model.live.voice.watching.update(cx, |w, cx| w.remove(uid, cx));
        }
        if fullscreen {
            set_fullscreen(false, cx);
        }
    } else {
        actions::voice::stop_watching_stream(uid, cx);
    }
}

/// The renderer's `VideoHub` handle for tests.
pub fn hub(cx: &mut App) -> VideoHub {
    VideoHub::global(cx)
}

#[cfg(test)]
mod tests {
    use super::{StreamGain, fit_card};

    #[test]
    fn focused_card_matches_stream_footage_aspect_ratio() {
        // Unmeasured stage returns None (falls back to filling until measured).
        assert_eq!(fit_card((0., 640.), (1920, 1080), 1.), None);
        assert_eq!(fit_card((1000., 0.), (1920, 1080), 1.), None);

        // Wide stage with 16:9 stream: height-constrained, hugs footage width with no side bars.
        let (w, h) = fit_card((1600., 646.), (1920, 1080), 1.).unwrap();
        assert_eq!((w, h), (1147., 646.));
        assert!(((w - 2.) / (h - 2.) - 16. / 9.).abs() < 0.005);

        // Tall/narrow stage with 16:9 stream: width-constrained, hugs footage height with no top/bottom bars.
        let (w, h) = fit_card((1036., 646.), (1920, 1080), 1.).unwrap();
        assert_eq!((w, h), (1036., 584.));
        assert!(((w - 2.) / (h - 2.) - 16. / 9.).abs() < 0.005);

        // 16:10 laptop stream (e.g. 2304x1440 / 2560x1600): hugs 16:10 exactly.
        let (w, h) = fit_card((1036., 646.), (2304, 1440), 1.).unwrap();
        assert_eq!((w, h), (1032., 646.));
        assert!(((w - 2.) / (h - 2.) - 1.6).abs() < 0.005);

        // Portrait stream: tall narrow card centered in the stage.
        let (w, h) = fit_card((1036., 646.), (1080, 1920), 1.).unwrap();
        assert_eq!((w, h), (364., 646.));
        assert!(((w - 2.) / (h - 2.) - 9. / 16.).abs() < 0.005);

        // Ultrawide 21:9 stream: wide short card.
        let (w, h) = fit_card((1036., 646.), (3440, 1440), 1.).unwrap();
        assert_eq!((w, h), (1036., 435.));
        assert!(((w - 2.) / (h - 2.) - 3440. / 1440.).abs() < 0.005);

        // Unknown dimensions (0x0) default to 16:9.
        assert_eq!(fit_card((1036., 646.), (0, 0), 1.), Some((1036., 584.)));
    }

    #[test]
    fn our_own_preview_mutes_the_stream_gain_and_releasing_the_view_restores_it_exactly() {
        use decibell_model::live::voice::gain::percent_to_gain;
        // The slider at 60 %, then our own stream focused: 0.
        let mut gain = StreamGain::new();
        let g60 = percent_to_gain(60.0);
        assert_eq!(gain.set(60), Some(g60));
        assert_eq!(gain.preview(true), Some(0.0));
        assert_eq!(gain.preview(true), None, "still ours: nothing sent");
        // The view is dropped while previewing (Stop watching / Stop sharing / leaving): exactly
        // the slider's value comes back, once.
        assert_eq!(gain.release(), Some(g60));
        assert_eq!(gain.release(), None);

        // Switching from our preview to someone else's stream restores it too (including >100%).
        let mut gain = StreamGain::with_volume(200);
        assert_eq!(gain.preview(true), Some(0.0));
        assert_eq!(gain.preview(false), Some(percent_to_gain(200.0)));
        assert_eq!(gain.release(), None, "a view that isn't previewing leaves the gain alone");

        // A view that never showed our stream never touches the gain when it goes.
        let mut gain = StreamGain::new();
        let g35 = percent_to_gain(35.0);
        assert_eq!(gain.set(35), Some(g35));
        assert_eq!(gain.set(35), None);
        assert_eq!(gain.preview(false), None);
        assert_eq!(gain.release(), None);

        // Muted by the slider (0), then our preview, then released: back to 0, not 100.
        let mut gain = StreamGain::new();
        assert_eq!(gain.set(0), Some(0.0));
        assert_eq!(gain.preview(true), Some(0.0));
        assert_eq!(gain.release(), Some(0.0));
    }

    #[test]
    fn stats_overlay_formats_chroma_and_encode_decode_paths() {
        use super::{format_bitrate_target, format_chroma, format_decode_path, format_encode_path, format_live_bitrate};
        use decibell_model::live::voice::codecs::VideoCodec;
        use decibell_video::{Codec, DecodeBackend, DecodePath, EncodeBackend, StreamStats};

        let empty = StreamStats::default();
        assert_eq!(format_chroma(&empty), "—");
        assert_eq!(format_decode_path(&empty), "—");
        assert_eq!(format_encode_path(&empty, None, VideoCodec::H265), "—");
        assert_eq!(format_encode_path(&empty, None, VideoCodec::H264Sw), "Software");
        assert_eq!(format_encode_path(&empty, Some("NVENC (NVIDIA)"), VideoCodec::H265), "Hardware (NVENC)");
        assert_eq!(format_encode_path(&empty, Some("VAAPI (AMD)"), VideoCodec::H265), "Hardware (VA-API)");
        assert_eq!(format_encode_path(&empty, Some("Software (SVT-AV1)"), VideoCodec::Av1), "Software (SVT-AV1)");

        let crisp_444 = StreamStats {
            codec: Some(Codec::Hevc),
            path: Some(DecodePath::Software),
            backend: Some(DecodeBackend::Software),
            width: 2560,
            height: 1440,
            chroma_444: true,
            encode_backend: Some(EncodeBackend::Nvenc),
            ..StreamStats::default()
        };
        assert_eq!(format_chroma(&crisp_444), "4:4:4");
        assert_eq!(format_encode_path(&crisp_444, None, VideoCodec::H265), "Hardware (NVENC)");
        assert_eq!(format_decode_path(&crisp_444), "Software (FFmpeg)");

        let hw_av1 = StreamStats {
            codec: Some(Codec::Av1),
            path: Some(DecodePath::Hardware),
            backend: Some(DecodeBackend::D3d11va),
            width: 1920,
            height: 1080,
            chroma_444: false,
            encode_backend: Some(EncodeBackend::SoftwareSvtAv1),
            ..StreamStats::default()
        };
        assert_eq!(format_chroma(&hw_av1), "4:2:0");
        assert_eq!(format_encode_path(&hw_av1, None, VideoCodec::Av1), "Software (SVT-AV1)");
        assert_eq!(format_decode_path(&hw_av1), "Hardware (D3D11VA)");

        let sw_av1 = StreamStats {
            codec: Some(Codec::Av1),
            path: Some(DecodePath::Software),
            backend: Some(DecodeBackend::Software),
            ..hw_av1
        };
        assert_eq!(format_decode_path(&sw_av1), "Software (dav1d)");

        assert_eq!(format_live_bitrate(0.0), "—");
        assert_eq!(format_live_bitrate(650.4), "650 kbps");
        assert_eq!(format_live_bitrate(8_420.0), "8.4 Mbps");

        use decibell_core::media::stream_counters::OutgoingBitrateState;
        assert_eq!(format_bitrate_target(OutgoingBitrateState::default()), None);
        assert_eq!(
            format_bitrate_target(OutgoingBitrateState {
                effective_picture_kbps: 9_200,
                configured_picture_kbps: 9_200,
                auto_bitrate: true,
                congested: false,
            }),
            Some(("9.2 Mbps (Auto)".into(), false))
        );
        assert_eq!(
            format_bitrate_target(OutgoingBitrateState {
                effective_picture_kbps: 5_800,
                configured_picture_kbps: 9_200,
                auto_bitrate: true,
                congested: true,
            }),
            Some(("5.8 Mbps / 9.2 Mbps (Congested)".into(), true))
        );
        assert_eq!(
            format_bitrate_target(OutgoingBitrateState {
                effective_picture_kbps: 7_400,
                configured_picture_kbps: 9_200,
                auto_bitrate: true,
                congested: false,
            }),
            Some(("7.4 Mbps / 9.2 Mbps (Recovering)".into(), true))
        );
        assert_eq!(
            format_bitrate_target(OutgoingBitrateState {
                effective_picture_kbps: 10_000,
                configured_picture_kbps: 10_000,
                auto_bitrate: false,
                congested: false,
            }),
            Some(("10 Mbps (Manual)".into(), false))
        );
    }

    #[test]
    fn relative_rewind_step_clamps_and_snaps_to_live_under_5s() {
        use super::{StepOutcome, step_behind_live_ms};

        // Live + Right arrow is a no-op.
        assert_eq!(step_behind_live_ms(0, 5_000, 30_000, false), StepOutcome::NoOp);
        // Live + Left arrow rewinds 5 s (or clamps to available window).
        assert_eq!(
            step_behind_live_ms(0, -5_000, 30_000, false),
            StepOutcome::Seek { offset_from_live_ms: 5_000 }
        );
        assert_eq!(
            step_behind_live_ms(0, -5_000, 3_200, false),
            StepOutcome::Seek { offset_from_live_ms: 3_200 }
        );
        // Repeated Left arrows accumulate and stop at the oldest buffer edge without redundant seeks.
        assert_eq!(
            step_behind_live_ms(5_000, -5_000, 12_000, true),
            StepOutcome::Seek { offset_from_live_ms: 10_000 }
        );
        assert_eq!(
            step_behind_live_ms(10_000, -5_000, 12_000, true),
            StepOutcome::Seek { offset_from_live_ms: 12_000 }
        );
        assert_eq!(step_behind_live_ms(12_000, -5_000, 12_000, true), StepOutcome::NoOp);

        // Right arrow skips forward 5 s when >= 5 s + LIVE_SNAP_MS behind Live.
        assert_eq!(
            step_behind_live_ms(12_000, 5_000, 30_000, true),
            StepOutcome::Seek { offset_from_live_ms: 7_000 }
        );
        // Less than 5 s in the past (or landing within LIVE_SNAP_MS) brings us Live.
        assert_eq!(step_behind_live_ms(4_999, 5_000, 30_000, true), StepOutcome::ReturnToLive);
        assert_eq!(step_behind_live_ms(2_000, 5_000, 30_000, true), StepOutcome::ReturnToLive);
        assert_eq!(step_behind_live_ms(5_200, 5_000, 30_000, true), StepOutcome::ReturnToLive);
    }

    #[test]
    fn bottom_edge_rewind_rail_respects_proximity_and_states() {
        use super::{REWIND_TRIGGER_ZONE, in_bottom_rewind_zone, should_show_rewind_rail};
        use gpui::px;

        // Unavailable: always hidden regardless of hover/pause.
        assert!(!should_show_rewind_rail(false, true, true, true, true, true));
        // Live + upper/middle hover: stays completely hidden.
        assert!(!should_show_rewind_rail(true, false, false, false, false, true));
        // Live + bottom proximity zone + overlay awake: wakes rail.
        assert!(should_show_rewind_rail(true, false, false, true, false, true));
        // Live + pointer rested in bottom zone after overlay auto-hide: hides rail.
        assert!(!should_show_rewind_rail(true, false, false, true, false, false));
        // Direct hover/drag on controls or track: stays visible even after overlay timer.
        assert!(should_show_rewind_rail(true, true, false, false, false, false));
        // Rewound + playing: shows while overlay is awake, hides cleanly once pointer rests.
        assert!(should_show_rewind_rail(true, false, false, false, true, true));
        assert!(!should_show_rewind_rail(true, false, false, false, true, false));
        // Paused: stays visible even when pointer is elsewhere and overlay timed out.
        assert!(should_show_rewind_rail(true, false, true, false, true, false));

        // Bottom proximity band geometry.
        let bounds = gpui::Bounds::new(gpui::point(px(100.), px(50.)), gpui::size(px(1280.), px(720.)));
        assert!(!in_bottom_rewind_zone(bounds, px(400.), REWIND_TRIGGER_ZONE));
        assert!(!in_bottom_rewind_zone(bounds, px(770. - REWIND_TRIGGER_ZONE - 1.), REWIND_TRIGGER_ZONE));
        assert!(in_bottom_rewind_zone(bounds, px(770. - REWIND_TRIGGER_ZONE), REWIND_TRIGGER_ZONE));
        assert!(in_bottom_rewind_zone(bounds, px(768.), REWIND_TRIGGER_ZONE));
        assert!(!in_bottom_rewind_zone(bounds, px(775.), REWIND_TRIGGER_ZONE));
        assert!(!in_bottom_rewind_zone(gpui::Bounds::default(), px(0.), REWIND_TRIGGER_ZONE));
    }
}
